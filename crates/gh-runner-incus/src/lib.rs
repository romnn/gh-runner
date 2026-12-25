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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::net::{IpAddr, Ipv4Addr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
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
#[derive(Debug)]
pub struct Incus {
    /// The `incus` program, which a test replaces.
    program: PathBuf,
    /// Held by a launch into a `dir` pool from its check of the free space until incus created
    /// the VM, so that one launch at a time copies an image.
    copying: tokio::sync::Mutex<()>,
    /// Held while a launch chooses a free address until incus reserved it, so that no two choose
    /// the same.
    assigning: tokio::sync::Mutex<()>,
}

impl Default for Incus {
    fn default() -> Self {
        Self {
            program: "incus".into(),
            copying: tokio::sync::Mutex::default(),
            assigning: tokio::sync::Mutex::default(),
        }
    }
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
    /// `incus info` names no current project.
    #[error("incus names no current project")]
    NoProject,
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
    /// incus does not list the network, or lists it without its config, as it does to users who may
    /// not change it.
    #[error(
        "incus does not show this user the addresses of the network {network}, as it does to \
         members of the group incus-admin"
    )]
    HiddenNetwork {
        /// The network's name.
        network: String,
    },
    /// Every address of the network is taken.
    #[error("no address of the network {network} is free")]
    NoFreeAddress {
        /// The network's name.
        network: String,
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
    /// Returns the remote and the project that are current in incus now, which
    /// `incus remote switch` and `incus project switch` change, with the configured storage pool,
    /// as `<remote>:<project>` or `<remote>:<project>/<pool>`.
    fn location<'a>(
        &'a self,
        configured: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<String>, ProviderError>> {
        Box::pin(async move {
            let incus = self.client(Location::default());
            let remote = incus.read(&["remote", "get-default"]).await?;
            let remote = remote.trim();
            // The remote is named, as another one can become current in between.
            let info = incus.read(&["info", &format!("{remote}:")]).await?;
            // YAML quotes a name that reads as a number.
            let project = info
                .lines()
                .skip_while(|line| *line != "environment:")
                .find_map(|line| line.strip_prefix("  project: "))
                .ok_or(IncusError::NoProject)?
                .trim_matches(['"', '\'']);
            let pool = configured
                .filter(|pool| !pool.is_empty())
                .map(|pool| format!("/{pool}"))
                .unwrap_or_default();
            Ok(Some(format!("{remote}:{project}{pool}")))
        })
    }

    /// Creates and starts the VM, and returns once it has an address.
    ///
    /// A `dir` pool copies the whole image for every VM, so a launch into one refuses with
    /// [`LaunchError::NoCapacity`] while incus creates another VM in such a pool, or when a
    /// filesystem incus writes the copies to lacks the space for them.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
        Box::pin(async move {
            let other = |err| LaunchError::Other(Box::new(err));
            let incus = self.client(Location::parse(vm.location.as_deref()));
            let pool = incus.pool().await.map_err(other)?;
            let copying = if pool.driver == "dir" {
                let Ok(copying) = self.copying.try_lock() else {
                    return Err(LaunchError::NoCapacity {
                        reason: "it creates another VM in a dir pool, one at a time".to_owned(),
                    });
                };
                if let Some(reason) = incus
                    .lacking_space(&pool.name, &vm.image)
                    .await
                    .map_err(other)?
                {
                    return Err(LaunchError::NoCapacity { reason });
                }
                Some(copying)
            } else {
                None
            };
            incus.create(vm).await.map_err(other)?;
            // Another launch may copy its image once incus created this VM, before it boots.
            // ast-grep-ignore: no-explicit-drop
            drop(copying);
            incus.start(vm).await.map_err(other)
        })
    }

    /// Deletes the instance by name in the remote and project of its location, and only when it
    /// carries gh-runner's marker.
    ///
    /// The location of a VM that gh-runner 0.2.1 or earlier created names neither, and the
    /// current ones apply.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Destroyed, ProviderError>> {
        Box::pin(async move {
            let incus = self.client(Location::parse(location));
            match incus.instance(name).await {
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
            match incus.incus(&["delete", "--force", name]).await {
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

impl Incus {
    /// Returns whether the VMs' disks go to a pool with the `dir` driver, which copies the whole
    /// image for every VM: the pool `name`, or the default profile's when it is `None` or empty.
    ///
    /// A pool that cannot be looked up counts as not `dir`, as this only decides a hint.
    pub async fn pool_copies_images(&self, name: Option<&str>) -> bool {
        let location = Location {
            pool: name.filter(|name| !name.is_empty()),
            ..Location::default()
        };
        let pool = self.client(location).pool().await;
        pool.is_ok_and(|pool| pool.driver == "dir")
    }

    fn client<'a>(&'a self, location: Location<'a>) -> Client<'a> {
        Client {
            provider: self,
            location,
        }
    }
}

/// Where a VM lives, as the core records it.
#[derive(Clone, Copy, Debug, Default)]
struct Location<'a> {
    /// The remote and the project, or `None` for the ones that are current in incus.
    project: Option<(&'a str, &'a str)>,
    /// The storage pool, or `None` for the default profile's.
    pool: Option<&'a str>,
}

impl<'a> Location<'a> {
    /// Reads a location as [`Incus::location`] writes it.
    ///
    /// A record of gh-runner 0.2.1 or earlier holds the pool alone.
    fn parse(location: Option<&'a str>) -> Self {
        let Some(location) = location else {
            return Self::default();
        };
        let Some((remote, project)) = location.split_once(':') else {
            return Self {
                project: None,
                pool: Some(location),
            };
        };
        // A project's name holds no slash.
        let (project, pool) = match project.split_once('/') {
            Some((project, pool)) => (project, Some(pool)),
            None => (project, None),
        };
        Self {
            project: Some((remote, project)),
            pool,
        }
    }
}

/// Runs `incus` for the VMs in one location.
struct Client<'a> {
    provider: &'a Incus,
    location: Location<'a>,
}

impl Client<'_> {
    /// Returns the storage pool the VMs' disks go to: the location's, or else the default
    /// profile's root disk pool, as gh-runner's images carry the `default` profile.
    async fn pool(&self) -> Result<Pool, IncusError> {
        let name = match self.location.pool {
            Some(name) => name.to_owned(),
            None => self
                .read(&["profile", "device", "get", "default", "root", "pool"])
                .await?
                .trim()
                .to_owned(),
        };
        let command = ["storage", "list", "--format", "json"];
        let pools: Vec<Pool> = parse(&command, &self.read(&command).await?)?;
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
    async fn lacking_space(&self, pool: &str, image: &str) -> Result<Option<String>, IncusError> {
        if self.read(&["remote", "get-default"]).await?.trim() != "local" {
            return Ok(None);
        }
        let Some(image_size) = self.image_size(image).await? else {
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
    async fn image_size(&self, image: &str) -> Result<Option<u64>, IncusError> {
        let image = image.strip_prefix("local:").unwrap_or(image);
        // An empty name stands for an image incus resolves itself.
        if image.is_empty() {
            return Ok(None);
        }
        let command = ["image", "list", image, "--format", "json"];
        let images: Vec<Image> = parse(&command, &self.read(&command).await?)?;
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

impl Client<'_> {
    /// Creates the VM, with gh-runner's marker, from its image.
    async fn create(&self, vm: &VmSpec) -> Result<(), IncusError> {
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
        if let Some(pool) = self.location.pool {
            init.extend(["-s", pool]);
        }
        let root = vm
            .disk
            .map(|disk| format!("root,size={}MiB", disk.whole_mib()));
        if let Some(root) = &root {
            init.extend(["-d", root]);
        }
        self.incus(&init).await.map(drop)
    }

    /// Starts the created VM, and returns once it runs and has an address.
    async fn start(&self, vm: &VmSpec) -> Result<Vm, IncusError> {
        let name = vm.name.as_str();
        let instance = self.instance(name).await?;
        let nics = instance.nics();
        let nic = nics.first().ok_or_else(|| IncusError::NoNetwork {
            name: name.to_owned(),
        })?;
        let assigned = self.assign_address(name, nic).await?;
        for other in nics.iter().skip(1) {
            self.assign_address(name, other).await?;
        }
        self.incus(&["start", name]).await?;
        let address = match assigned {
            Some(address) => address,
            None => self.wait_for_address(name, nic).await?,
        };
        Ok(Vm {
            address: IpAddr::V4(address),
            os: instance.os(),
            arch: instance.arch()?,
        })
    }

    /// Assigns the stopped VM `vm` a free address on the network of `nic` and lets it use no
    /// other there, or returns `None` on a network where gh-runner assigns none; see
    /// [`Network::addresses`].
    async fn assign_address(&self, vm: &str, nic: &Nic) -> Result<Option<Ipv4Addr>, IncusError> {
        let Some(network) = self.managed_network(nic).await? else {
            return Ok(None);
        };
        let Some(addresses) = network.addresses()? else {
            return Ok(None);
        };
        // The leases include the addresses assigned to other VMs, running or not.
        let _assigning = self.provider.assigning.lock().await;
        let leased: HashSet<Ipv4Addr> = self
            .leases(&network.name)
            .await?
            .iter()
            .filter_map(|lease| lease.address.parse().ok())
            .collect();
        let address = choose_address(&addresses, &leased, vm).ok_or(IncusError::NoFreeAddress {
            network: network.name,
        })?;
        self.incus(&[
            "config",
            "device",
            "override",
            vm,
            &nic.device,
            &format!("ipv4.address={address}"),
            "security.ipv4_filtering=true",
        ])
        .await?;
        Ok(Some(address))
    }

    /// Returns the network `nic` is on, or `None` when incus does not manage it.
    async fn managed_network(&self, nic: &Nic) -> Result<Option<Network>, IncusError> {
        // The bridge of a managed network can also be named as an interface of the host.
        let Some(name) = nic.network.as_ref().or(nic.parent.as_ref()) else {
            return Ok(None);
        };
        let command = ["network", "list", "--format", "json"];
        let networks: Vec<Network> = parse(&command, &self.read(&command).await?)?;
        match networks.into_iter().find(|network| network.name == *name) {
            Some(network) => Ok(network.managed.then_some(network)),
            None if nic.network.is_none() => Ok(None),
            None => Err(IncusError::HiddenNetwork {
                network: name.clone(),
            }),
        }
    }

    async fn leases(&self, network: &str) -> Result<Vec<Lease>, IncusError> {
        let command = ["network", "list-leases", network, "--format", "json"];
        parse(&command, &self.read(&command).await?)
    }

    /// Returns the address the running VM `vm` got on `nic`, once it has one.
    async fn wait_for_address(&self, vm: &str, nic: &Nic) -> Result<Ipv4Addr, IncusError> {
        let deadline = Instant::now() + ADDRESS_TIMEOUT;
        loop {
            let mut address = self.instance(vm).await?.agent_address(nic);
            if address.is_none()
                && let Some(network) = &nic.network
            {
                // Guests without the incus agent, such as Windows, report no addresses; the managed
                // network's DHCP lease for the interface's MAC address has it instead.
                address = lease_address(&self.leases(network).await?, nic);
            }
            if let Some(address) = address {
                return Ok(address);
            }
            if Instant::now() >= deadline {
                return Err(IncusError::NoAddress {
                    name: vm.to_owned(),
                });
            }
            tokio::time::sleep(ADDRESS_POLL_INTERVAL).await;
        }
    }

    async fn instance(&self, name: &str) -> Result<Instance, IncusError> {
        let command = ["list", name, "--format", "json"];
        let instances: Vec<Instance> = parse(&command, &self.read(&command).await?)?;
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
    async fn incus(&self, args: &[&str]) -> Result<String, IncusError> {
        let mut command = self.command();
        command.args(args);
        finish(command.output().await, args)
    }

    /// Runs `incus` with `args`, which only read, and returns its standard output, stopping it
    /// after [`READ_TIMEOUT`].
    async fn read(&self, args: &[&str]) -> Result<String, IncusError> {
        let mut command = self.command();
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
    fn command(&self) -> Command {
        let mut command = Command::new(&self.provider.program);
        command.stdin(Stdio::null()).kill_on_drop(true);
        if let Some((remote, project)) = self.location.project {
            command.env("INCUS_REMOTE", remote);
            command.env("INCUS_PROJECT", project);
        }
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        command
    }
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

/// A network as `incus network list --format json` describes it: one that incus manages, or an
/// interface of the host.
#[derive(Debug, Deserialize)]
struct Network {
    name: String,
    managed: bool,
    #[serde(rename = "type")]
    kind: String,
    /// The settings of a managed network, or nothing when this user may not see them.
    config: HashMap<String, String>,
}

impl Network {
    /// Returns the IPv4 addresses gh-runner can assign to VMs on this managed network: the DHCP
    /// ranges, or else the whole subnet, without incus's own address.
    ///
    /// Returns `None` where it assigns none, which is everywhere but on a Linux bridge with incus's
    /// own DHCP server, as `incus admin init` creates it.
    fn addresses(&self) -> Result<Option<Vec<Ipv4Addr>>, IncusError> {
        if self.kind != "bridge" {
            return Ok(None);
        }
        if self.config.is_empty() {
            return Err(IncusError::HiddenNetwork {
                network: self.name.clone(),
            });
        }
        let value = |key| self.config.get(key).map_or("", String::as_str);
        let dhcp = value("ipv4.dhcp").to_lowercase();
        if matches!(dhcp.as_str(), "false" | "0" | "no" | "off")
            || value("bridge.driver") == "openvswitch"
        {
            return Ok(None);
        }
        // Without addresses of its own, the bridge has `none` here, or nothing.
        let Some((own, subnet)) = parse_subnet(value("ipv4.address")) else {
            return Ok(None);
        };
        let ranges = match value("ipv4.dhcp.ranges") {
            "" => vec![subnet],
            ranges => ranges.split(',').filter_map(parse_range).collect(),
        };
        let addresses = ranges.into_iter().flatten();
        Ok(Some(addresses.filter(|address| *address != own).collect()))
    }
}

/// Reads an address with the length of its subnet's prefix, such as `10.144.119.1/24`, and returns
/// it with the addresses of the subnet's hosts.
fn parse_subnet(subnet: &str) -> Option<(Ipv4Addr, RangeInclusive<Ipv4Addr>)> {
    let (address, prefix) = subnet.split_once('/')?;
    let address: Ipv4Addr = address.parse().ok()?;
    let host_bits = u32::MAX.checked_shr(prefix.parse().ok()?).unwrap_or(0);
    let first = (address.to_bits() & !host_bits).checked_add(1)?;
    let last = (address.to_bits() | host_bits).checked_sub(1)?;
    Some((
        address,
        Ipv4Addr::from_bits(first)..=Ipv4Addr::from_bits(last),
    ))
}

/// Reads a range of addresses such as `10.144.119.10-10.144.119.99`.
fn parse_range(range: &str) -> Option<RangeInclusive<Ipv4Addr>> {
    let (first, last) = range.trim().split_once('-')?;
    Some(first.trim().parse().ok()?..=last.trim().parse().ok()?)
}

/// Returns one of `addresses` that is not `leased`, a different one for most names of a `vm`.
///
/// incus does not list the leases of other projects, so an address can turn out to be taken, and
/// the launch that follows a failed one, whose VM has another name, chooses another address.
fn choose_address(
    addresses: &[Ipv4Addr],
    leased: &HashSet<Ipv4Addr>,
    vm: &str,
) -> Option<Ipv4Addr> {
    let free: Vec<Ipv4Addr> = addresses
        .iter()
        .filter(|address| !leased.contains(address))
        .copied()
        .collect();
    let mut hasher = DefaultHasher::new();
    vm.hash(&mut hasher);
    let index = hasher.finish().checked_rem(free.len().try_into().ok()?)?;
    free.get(usize::try_from(index).ok()?).copied()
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

/// A network interface of an instance.
#[derive(Debug, PartialEq, Eq)]
struct Nic {
    /// The name of its device.
    device: String,
    hwaddr: String,
    /// The incus network it is on.
    network: Option<String>,
    /// The interface of the host it is on, when its device names no network.
    parent: Option<String>,
}

impl Instance {
    /// Returns the network interface devices by name, each with the MAC address it has: the one
    /// its device sets, or else the one incus generated.
    fn nics(&self) -> Vec<Nic> {
        self.expanded_devices
            .iter()
            .filter(|(_, config)| config.get("type").is_some_and(|kind| kind == "nic"))
            .filter_map(|(device, config)| {
                let hwaddr = config.get("hwaddr").or_else(|| {
                    self.expanded_config
                        .get(&format!("volatile.{device}.hwaddr"))
                })?;
                Some(Nic {
                    device: device.clone(),
                    hwaddr: hwaddr.clone(),
                    network: config.get("network").cloned(),
                    parent: config.get("parent").cloned(),
                })
            })
            .collect()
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
        ADDRESS_POLL_INTERVAL, ADDRESS_TIMEOUT, GIB, Incus, Instance, Lease, Location, Nic,
        SPARE_SPACE, lease_address, missing_space,
    };
    use gh_runner_core::provider::{Arch, Destroyed, GuestOs, Provider as _, VmSpec};
    use indoc::indoc;
    use std::net::Ipv4Addr;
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
    /// names its first interface `enp5s0` and also runs Docker's bridge.
    const WITH_AGENT: &str = indoc! {r#"{
        "name": "gh-runner-host-ubuntu22-2c-2g-abc123",
        "architecture": "x86_64",
        "expanded_config": {
            "image.os": "ubuntu",
            "volatile.eth0.hwaddr": "10:66:6a:10:b0:26",
            "volatile.eth1.hwaddr": "10:66:6a:10:b0:27"
        },
        "expanded_devices": {
            "eth0": {"name": "eth0", "network": "incusbr0", "type": "nic"},
            "eth1": {"name": "eth1", "network": "incusbr0", "type": "nic"},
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
        let nic = instance.nics().remove(0);
        assert_eq!(
            nic,
            Nic {
                device: "eth0".to_owned(),
                hwaddr: "10:66:6a:10:b0:26".to_owned(),
                network: Some("incusbr0".to_owned()),
                parent: None,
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
        let nic = instance.nics().remove(0);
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
        let nic = instance.nics().remove(0);
        assert_eq!(nic.network, None);
        assert_eq!(
            instance.agent_address(&nic),
            Some(Ipv4Addr::new(192, 168, 1, 20))
        );
        assert_eq!(instance.arch().unwrap(), Arch::Arm64);
    }

    /// A provider that runs the shell script `body` in `directory` in place of `incus`.
    #[cfg(unix)]
    fn fake(directory: &Path, body: &str) -> Incus {
        use std::os::unix::fs::PermissionsExt as _;

        let program = directory.join("incus");
        let script = format!("#!/bin/sh\ncd '{}'\n{body}", directory.display());
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Incus {
            program,
            ..Incus::default()
        }
    }

    /// Launches the VM `instance` where incus has the `networks`, and returns its address, or the
    /// error, and the commands that changed the VM.
    ///
    /// The leases of `incusbr0` hold 10.144.119.77 and every address assigned so far.
    #[cfg(unix)]
    async fn launch(instance: &str, networks: &str) -> (Result<String, String>, Vec<String>) {
        let directory = tempfile::tempdir().unwrap();
        let name = serde_json::from_str::<Instance>(instance).unwrap().name;
        let body = indoc::formatdoc! {r#"
            echo "$*" >> commands
            case "$*" in
            "profile device get "*) echo default ;;
            "storage list "*) echo '[{{"name": "default", "driver": "btrfs"}}]' ;;
            "network list "*) echo '{networks}' ;;
            "network list-leases incusbr0 "*)
                echo '[{{"hwaddr": "10:66:6a:7c:97:c6", "address": "10.144.119.77"}}'
                sed -n 's/.* ipv4.address=\([^ ]*\) .*/, {{"hwaddr": "", "address": "\1"}}/p' commands
                echo ']' ;;
            "list "*) echo '[{instance}]' ;;
            esac
        "#};
        let launched = fake(directory.path(), &body)
            .launch(&VmSpec {
                name: name.clone(),
                image: "gh-runner/ubuntu22".to_owned(),
                cpus: NonZeroU32::new(2).unwrap(),
                memory: "2GiB".parse().unwrap(),
                disk: None,
                location: None,
            })
            .await;
        let commands = std::fs::read_to_string(directory.path().join("commands")).unwrap();
        let changes = commands
            .lines()
            .filter(|command| command.starts_with("config ") || command.starts_with("start "))
            .map(|command| command.replace(&name, "vm"))
            .collect();
        let address = launched
            .map(|vm| vm.address.to_string())
            .map_err(|err| err.to_string());
        (address, changes)
    }

    /// Where incus leases the addresses, a VM gets a free one for each interface before it
    /// starts, and incus lets it use no other.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_vm_keeps_to_the_addresses_assigned_to_it() {
        // In each network, 10.144.119.77 is leased and one address is incus's own.
        for (config, free) in [
            (
                r#"{"ipv4.address": "10.144.119.73/29"}"#,
                &[
                    "10.144.119.74",
                    "10.144.119.75",
                    "10.144.119.76",
                    "10.144.119.78",
                ][..],
            ),
            (
                r#"{"ipv4.address": "10.144.119.1/24", "ipv4.dhcp.ranges": "10.144.119.76-10.144.119.77,10.144.119.90-10.144.119.90"}"#,
                &["10.144.119.76", "10.144.119.90"][..],
            ),
        ] {
            let networks = format!(
                r#"[{{"name": "incusbr0", "managed": true, "type": "bridge", "config": {config}}}]"#
            );
            let (address, changes) = launch(WITH_AGENT, &networks).await;

            let address = address.unwrap();
            assert!(free.contains(&address.as_str()), "{address}");
            let [first, second, start] = changes.try_into().unwrap();
            let assign = |interface: &str, address: &str| {
                format!(
                    "config device override vm {interface} ipv4.address={address} \
                     security.ipv4_filtering=true"
                )
            };
            assert_eq!(first, assign("eth0", &address));
            let mut others = free.iter().filter(|other| **other != address);
            assert!(
                others.any(|other| second == assign("eth1", other)),
                "{second}"
            );
            assert_eq!(start, "start vm");
        }
    }

    /// Where gh-runner assigns no address, the VM starts as it is, and its address is the one the
    /// agent reports, or else the network's lease.
    #[cfg(unix)]
    #[tokio::test]
    async fn elsewhere_a_vm_brings_its_own_address() {
        for (instance, network, expected) in [
            (
                WITH_AGENT,
                r#""type": "bridge", "config": {"ipv4.address": "none", "bridge.external_interfaces": "eth1"}"#,
                "10.144.119.20",
            ),
            (
                WITH_AGENT,
                r#""type": "bridge", "config": {"bridge.external_interfaces": "eth1"}"#,
                "10.144.119.20",
            ),
            (
                WITH_AGENT,
                r#""type": "bridge", "config": {"ipv4.address": "10.144.119.1/24", "ipv4.dhcp": "False"}"#,
                "10.144.119.20",
            ),
            (
                WITHOUT_AGENT,
                r#""type": "bridge", "config": {"ipv4.address": "10.144.119.1/24", "bridge.driver": "openvswitch"}"#,
                "10.144.119.77",
            ),
            (
                WITHOUT_AGENT,
                r#""type": "ovn", "config": {"ipv4.address": "10.144.119.1/24"}"#,
                "10.144.119.77",
            ),
        ] {
            let networks = format!(r#"[{{"name": "incusbr0", "managed": true, {network}}}]"#);
            let (address, changes) = launch(instance, &networks).await;

            assert_eq!(address.unwrap(), expected, "{network}");
            assert_eq!(changes, ["start vm"], "{network}");
        }
    }

    /// A VM does not start on a network that incus hides from this user, or shows without its
    /// config, as nothing tells then whether its addresses can be assigned.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_vm_does_not_start_on_a_hidden_network() {
        for networks in [
            "[]",
            r#"[{"name": "incusbr0", "managed": true, "type": "bridge", "config": {}}]"#,
        ] {
            let (address, changes) = launch(WITH_AGENT, networks).await;

            assert!(address.unwrap_err().contains("incus-admin"), "{networks}");
            assert_eq!(changes, [""; 0], "{networks}");
        }
    }

    /// A VM is deleted in the project it was launched in, also after another one became current;
    /// a location that names no project, as gh-runner 0.2.1 recorded it, means the current one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_vm_is_deleted_in_the_project_it_was_launched_in() {
        let directory = tempfile::tempdir().unwrap();
        // The VM is in the project `runners` of the remote `box`.
        let incus = fake(
            directory.path(),
            indoc! {r#"
                project=${INCUS_PROJECT:-$(cat current-project)}
                case "$*" in
                "remote get-default") echo box ;;
                "info box:") printf 'environment:\n  kernel: Linux\n  project: %s\n' "$project" ;;
                *) [ "${INCUS_REMOTE:-box}/$project" = box/runners ] || { echo '[]'; exit; } ;;
                esac
                case "$*" in
                "list gh-runner-a "*) echo '[{
                    "name": "gh-runner-a", "architecture": "x86_64", "state": null,
                    "expanded_config": {"user.gh-runner": "1"}, "expanded_devices": {}
                }]' ;;
                esac
            "#},
        );
        let switch = |project: &str| {
            std::fs::write(directory.path().join("current-project"), project).unwrap();
        };

        switch("runners");
        let location = incus.location(Some("cow")).await.unwrap();
        assert_eq!(location.as_deref(), Some("box:runners/cow"));

        switch("work");
        let deleted = incus.destroy("gh-runner-a", location.as_deref()).await;
        assert_eq!(deleted.unwrap(), Destroyed::Deleted);
        let absent = incus.destroy("gh-runner-a", Some("cow")).await;
        assert_eq!(absent.unwrap(), Destroyed::Absent);
        switch("runners");
        let deleted = incus.destroy("gh-runner-a", Some("cow")).await;
        assert_eq!(deleted.unwrap(), Destroyed::Deleted);
    }

    /// Launches a small VM through the provider, checks how incus runs it, and deletes it again.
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
        let client = incus.client(Location::default());
        // The agent runs commands once the guest is up, which can have an IPv6 address first.
        let is_ipv4 = |address: &str| address.parse::<Ipv4Addr>().is_ok();
        let guest_addresses = async {
            loop {
                match client.read(&["exec", &name, "--", "hostname", "-I"]).await {
                    Ok(addresses) if addresses.split_whitespace().any(is_ipv4) => return addresses,
                    _ => tokio::time::sleep(ADDRESS_POLL_INTERVAL).await,
                }
            }
        };
        let guest_addresses = tokio::time::timeout(ADDRESS_TIMEOUT, guest_addresses).await;
        let instance = client.instance(&name).await.map_err(|err| err.to_string());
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
        // The guest got the address assigned to it, and can use no other.
        let guest_addresses = guest_addresses.unwrap();
        let assigned = vm.address.to_string();
        assert!(
            guest_addresses
                .split_whitespace()
                .any(|address| address == assigned),
            "{guest_addresses}"
        );
        let instance = instance.unwrap();
        let filter = instance.expanded_devices["eth0"].get("security.ipv4_filtering");
        assert_eq!(filter.map(String::as_str), Some("true"));
        // A host that restarts leaves the VM stopped for the next start to delete.
        let autostart = instance.expanded_config.get("boot.autostart");
        assert_eq!(autostart.map(String::as_str), Some("false"));
        assert_eq!(first.unwrap(), Destroyed::Deleted);
        assert_eq!(second.unwrap(), Destroyed::Absent);
    }
}
