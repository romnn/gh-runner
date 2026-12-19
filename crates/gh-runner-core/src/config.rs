//! The `gh-runner.toml` configuration: discovery, layering, parsing, defaults, validation and
//! label derivation.
//!
//! The settings come from one file `--config` names, or from every `gh-runner.toml` discovery
//! finds, which [`ConfigFiles`] merges, the nearer file winning.

use serde::Deserialize;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

/// The validated settings of every config file read, merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The CPUs all VMs together may use.
    pub cpu_budget: NonZeroU32,
    /// The memory all VMs together may use.
    pub memory_budget: Size,
    /// The incus storage pool for incus VMs, or `None` for incus's default pool.
    pub incus_storage_pool: Option<String>,
    /// tart's home directory for tart VMs, as an absolute path, or `None` when it is unknown
    /// and tart picks its own default.
    pub tart_home: Option<String>,
    /// How long a VM ready to register waits while idle runners of other machines could take
    /// the jobs it would run, or `None` when it registers without looking.
    pub other_runners_grace: Option<Duration>,
    /// The runner kinds, each with a label no other kind has, in the order their labels first
    /// appear in the files.
    pub runners: Vec<RunnerKind>,
}

/// One `[[runners]]` entry: the VM a job with its label gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerKind {
    /// The repositories whose jobs this kind runs, never empty.
    pub repositories: Vec<RepositoryPattern>,
    /// The provider that creates the VM.
    pub provider: ProviderKind,
    /// The local base image the VM is created from.
    pub image: String,
    /// The label a workflow selects this kind with, as `runs-on: <label>`.
    pub label: Label,
    /// The VM's CPUs.
    pub cpus: NonZeroU32,
    /// The VM's memory.
    pub memory: Size,
    /// The size of the VM's root disk, or `None` for the image's own size.
    pub disk: Option<Size>,
    /// The ids of the public repositories this kind may serve; every other public repository
    /// is refused.
    pub public_repositories: BTreeSet<u64>,
}

impl RunnerKind {
    /// Returns whether this kind may serve the public repository with the id `repository`.
    #[must_use]
    pub fn allows_public(&self, repository: u64) -> bool {
        self.public_repositories.contains(&repository)
    }
}

/// The provider that creates a runner kind's VMs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// incus, for Linux and Windows guests.
    Incus,
    /// tart, for macOS guests on a Mac.
    Tart,
}

impl ProviderKind {
    /// Returns whether the provider runs on this host: incus on Linux, tart on macOS.
    #[must_use]
    pub fn runs_here(self) -> bool {
        match self {
            Self::Incus => cfg!(target_os = "linux"),
            Self::Tart => cfg!(target_os = "macos"),
        }
    }

    /// Returns the operating system of the hosts the provider runs on, for messages.
    #[must_use]
    pub fn host(self) -> &'static str {
        match self {
            Self::Incus => "Linux",
            Self::Tart => "macOS",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Incus => "incus",
            Self::Tart => "tart",
        })
    }
}

/// A GitHub repository's full name, written `owner/name`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepositoryName {
    /// The user or organization that owns the repository.
    pub owner: String,
    /// The repository's name.
    pub name: String,
}

impl RepositoryName {
    /// Returns whether both name the same repository, which GitHub compares
    /// case-insensitively.
    #[must_use]
    pub fn eq_ignore_ascii_case(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.name.eq_ignore_ascii_case(&other.name)
    }
}

impl FromStr for RepositoryName {
    type Err = ConfigError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.split_once('/') {
            Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
                Ok(Self {
                    owner: owner.to_owned(),
                    name: name.to_owned(),
                })
            }
            _ => Err(ConfigError::InvalidRepository {
                repository: input.to_owned(),
            }),
        }
    }
}

impl TryFrom<String> for RepositoryName {
    type Error = ConfigError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        input.parse()
    }
}

impl From<RepositoryName> for String {
    fn from(repository: RepositoryName) -> Self {
        repository.to_string()
    }
}

impl fmt::Display for RepositoryName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

/// A `repositories` entry of a runner kind: the repositories whose jobs it runs, among those
/// the `gh` login can administer.
///
/// Matching ignores case, as GitHub does.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum RepositoryPattern {
    /// `*`: every repository.
    Any,
    /// `owner/*`: every repository of one user or organization.
    Owner(String),
    /// `owner/name`: exactly one repository.
    Exact(RepositoryName),
}

impl RepositoryPattern {
    /// Returns whether `repository` is one this pattern names.
    #[must_use]
    pub fn matches(&self, repository: &RepositoryName) -> bool {
        match self {
            Self::Any => true,
            Self::Owner(owner) => owner.eq_ignore_ascii_case(&repository.owner),
            Self::Exact(exact) => exact.eq_ignore_ascii_case(repository),
        }
    }
}

impl FromStr for RepositoryPattern {
    type Err = ConfigError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let invalid = || ConfigError::InvalidPattern {
            pattern: input.to_owned(),
        };
        if input == "*" {
            return Ok(Self::Any);
        }
        let repository: RepositoryName = input.parse().map_err(|_| invalid())?;
        if repository.owner.contains('*') {
            return Err(invalid());
        }
        match repository.name.as_str() {
            "*" => Ok(Self::Owner(repository.owner)),
            name if name.contains('*') => Err(invalid()),
            _ => Ok(Self::Exact(repository)),
        }
    }
}

impl TryFrom<String> for RepositoryPattern {
    type Error = ConfigError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        input.parse()
    }
}

/// A runner kind's label, `<name>-<cpus>c-<memory in whole GiB>g` in lowercase.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(String);

impl Label {
    /// The longest label that still fits in a VM name, which is a hostname of at most 63
    /// characters, beside `gh-runner-` and a 12-character random suffix.
    pub const MAX_LEN: usize = 40;

    /// Returns the label as GitHub shows it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Label {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// An amount of memory or disk, in bytes.
///
/// In TOML, a size is a string such as `"16GiB"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct Size(u64);

impl Size {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    pub(crate) fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Returns the size in bytes.
    #[must_use]
    pub fn bytes(self) -> u64 {
        self.0
    }

    /// Returns the size in whole MiB, rounded down.
    #[must_use]
    pub fn whole_mib(self) -> u64 {
        self.0 / Self::MIB
    }

    /// Returns the size in whole GiB, rounded down.
    #[must_use]
    pub fn whole_gib(self) -> u64 {
        self.0 / Self::GIB
    }
}

impl FromStr for Size {
    type Err = SizeError;

    /// Parses a whole number followed by `GiB`, `MiB`, `GB` or `MB`, such as `16GiB`.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let invalid = || SizeError {
            input: input.to_owned(),
        };
        let trimmed = input.trim();
        let digits_end = trimmed
            .find(|character: char| !character.is_ascii_digit())
            .ok_or_else(invalid)?;
        let (number, unit) = trimmed.split_at(digits_end);
        let number: u64 = number.parse().map_err(|_| invalid())?;
        let unit_bytes = match unit.trim_start() {
            "GiB" => Self::GIB,
            "MiB" => Self::MIB,
            "GB" => 1_000_000_000,
            "MB" => 1_000_000,
            _ => return Err(invalid()),
        };
        number.checked_mul(unit_bytes).map(Self).ok_or_else(invalid)
    }
}

impl TryFrom<String> for Size {
    type Error = SizeError;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        input.parse()
    }
}

impl fmt::Display for Size {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_multiple_of(Self::GIB) {
            write!(formatter, "{}GiB", self.0 / Self::GIB)
        } else {
            write!(formatter, "{}MiB", self.0 / Self::MIB)
        }
    }
}

/// A size that is not a whole number followed by a known unit.
#[derive(Debug, thiserror::Error)]
#[error("invalid size {input:?}: expected a whole number followed by GiB, MiB, GB or MB")]
pub struct SizeError {
    input: String,
}

/// What this machine provides when the config does not say: the budgets and tart's home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostResources {
    /// The number of logical CPUs.
    pub cpus: NonZeroU32,
    /// The physical memory.
    pub memory: Size,
    /// tart's own home as an absolute path: `TART_HOME`, or else `~/.tart`.
    pub tart_home: Option<String>,
}

impl HostResources {
    /// Reads this machine's logical CPUs, its physical memory and tart's home.
    ///
    /// # Errors
    ///
    /// Returns [`HostError`] when the operating system does not report them.
    pub fn detect() -> Result<Self, HostError> {
        let cpus = std::thread::available_parallelism().map_err(HostError::Cpus)?;
        let mut system = sysinfo::System::new().map_err(HostError::Memory)?;
        system.refresh_memory();
        // A cleanup record names the home its VM lives in, so a later start with another
        // `TART_HOME` still deletes it.
        let tart_home = std::env::var_os("TART_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".tart")))
            .and_then(|home| std::path::absolute(home).ok())
            .and_then(|home| home.into_os_string().into_string().ok());
        Ok(Self {
            cpus: NonZeroU32::try_from(cpus).unwrap_or(NonZeroU32::MAX),
            memory: Size(system.total_memory()),
            tart_home,
        })
    }
}

/// This machine's CPUs or memory could not be read.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// The number of logical CPUs is unknown.
    #[error("failed to read the number of CPUs")]
    Cpus(#[source] std::io::Error),
    /// The physical memory is unknown.
    #[error("failed to read the physical memory")]
    Memory(#[source] sysinfo::Error),
}

/// A config file that cannot be read or does not describe a valid setup.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A config file could not be read.
    #[error("failed to read config file {path}")]
    Read {
        /// The config file.
        path: PathBuf,
        /// The read error.
        #[source]
        source: std::io::Error,
    },
    /// Discovery found no config file, and `--config` names none.
    #[error(
        // thiserror takes a plain format string, so `indoc!` cannot write it.
        // ast-grep-ignore: rust-multiline-string-needs-indoc
        "found no config file; create one at one of these paths, or name one with --config:\n{}",
        list_paths(searched)
    )]
    NoConfigFile {
        /// Where discovery looked, lowest precedence first.
        searched: Vec<PathBuf>,
    },
    /// A configured tart home cannot be made an absolute UTF-8 path.
    #[error("cannot resolve the tart home {home:?} of {path} to an absolute path")]
    TartHome {
        /// The config file that sets it.
        path: PathBuf,
        /// The home as configured.
        home: String,
    },
    /// A config file is not valid TOML, has unknown keys, or has values of the wrong type.
    #[error("invalid config file {path}")]
    Parse {
        /// The config file.
        path: PathBuf,
        /// The TOML error.
        #[source]
        source: toml::de::Error,
    },
    /// A repository is not written `owner/name`.
    #[error("invalid repository {repository:?}: expected owner/name")]
    InvalidRepository {
        /// The repository as written.
        repository: String,
    },
    /// A runner's `repositories` entry is not `*`, `owner/*` or `owner/name`.
    #[error("invalid repositories entry {pattern:?}: expected *, owner/* or owner/name")]
    InvalidPattern {
        /// The entry as written.
        pattern: String,
    },
    /// A runner names no repositories.
    #[error("runner {label} in {path} has an empty `repositories` list")]
    NoRepositories {
        /// The runner's label.
        label: Label,
        /// The config file that defines it.
        path: PathBuf,
    },
    /// No config file defines a runner kind.
    #[error("the config has no [[runners]]")]
    NoRunners,
    /// A derived label is not a valid hostname part.
    #[error(
        "runner label {label:?} in {path} must be at most {max} characters of a-z, 0-9 and -; \
         set `name` on the runner",
        max = Label::MAX_LEN
    )]
    InvalidLabel {
        /// The derived label.
        label: String,
        /// The config file that defines the runner.
        path: PathBuf,
    },
    /// Two runner kinds of one config file derive the same label.
    #[error("two runners in {path} have the label {label}; give one of them a different `name`")]
    DuplicateLabel {
        /// The shared label.
        label: Label,
        /// The config file that defines both.
        path: PathBuf,
    },
    /// A tart runner sets `disk`, which only incus supports.
    #[error("runner {label} in {path} sets `disk`, which only incus runners support")]
    DiskOnTart {
        /// The runner's label.
        label: Label,
        /// The config file that defines it.
        path: PathBuf,
    },
}

/// Formats `paths` one per line, indented.
fn list_paths(paths: &[PathBuf]) -> String {
    let lines: Vec<String> = paths
        .iter()
        .map(|path| format!("  {}", path.display()))
        .collect();
    lines.join("\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    cpu_budget: Option<NonZeroU32>,
    memory_budget: Option<Size>,
    other_runners_grace_secs: Option<u64>,
    #[serde(default)]
    incus: RawIncus,
    #[serde(default)]
    tart: RawTart,
    #[serde(default)]
    runners: Vec<RawRunner>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIncus {
    storage_pool: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTart {
    home: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRunner {
    repositories: Vec<RepositoryPattern>,
    provider: ProviderKind,
    image: String,
    name: Option<String>,
    cpus: NonZeroU32,
    memory: Size,
    disk: Option<Size>,
    #[serde(default)]
    public_repositories: BTreeSet<u64>,
}

/// The config files to read, lowest precedence first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sources {
    /// The one file `--config` names, which must be readable.
    File(PathBuf),
    /// The files discovery looks for; one that does not exist is skipped.
    Discovered(Vec<PathBuf>),
}

impl Sources {
    /// Returns the files discovery looks for from `working_directory`:
    /// `~/.config/gh-runner/gh-runner.toml`, then the `gh-runner.toml` of every directory from
    /// the root down to `working_directory`.
    #[must_use]
    pub fn discover(working_directory: &Path) -> Self {
        Self::Discovered(candidates(dirs::home_dir().as_deref(), working_directory))
    }
}

/// Returns the user's config file in `home`, then the `gh-runner.toml` of every directory from
/// the root down to `working_directory`.
fn candidates(home: Option<&Path>, working_directory: &Path) -> Vec<PathBuf> {
    let user = home.map(|home| home.join(".config").join("gh-runner").join(CONFIG_FILE));
    let mut directories: Vec<PathBuf> = working_directory
        .ancestors()
        .map(|directory| directory.join(CONFIG_FILE))
        .collect();
    directories.reverse();
    user.into_iter().chain(directories).collect()
}

/// The name of a config file.
const CONFIG_FILE: &str = "gh-runner.toml";

/// The settings of the config files read, merged.
///
/// A nearer file's machine setting replaces a farther one's, key by key, and a nearer file's
/// runner replaces the farther one with the same label.
#[derive(Debug)]
pub struct ConfigFiles {
    /// The files read, lowest precedence first.
    read: Vec<PathBuf>,
    /// The files looked for, lowest precedence first.
    searched: Vec<PathBuf>,
    merged: Layer,
}

/// The settings of one config file, or of several merged.
#[derive(Debug, Default)]
struct Layer {
    cpu_budget: Option<NonZeroU32>,
    memory_budget: Option<Size>,
    incus_storage_pool: Option<String>,
    /// An absolute path, a relative one resolved against the directory of its file.
    tart_home: Option<String>,
    other_runners_grace_secs: Option<u64>,
    /// One per label, in the order the labels first appear.
    runners: Vec<Definition>,
}

/// The `[[runners]]` entries of one config file that derive the same label, checked only once
/// they win, so that a runner being edited breaks neither the image commands nor a farther
/// file that a nearer one overrides.
#[derive(Debug)]
struct Definition {
    /// The derived label, not yet checked to be a hostname part.
    label: String,
    /// The config file that defines it.
    path: PathBuf,
    /// More than one only when the file repeats the label.
    runners: Vec<RawRunner>,
}

impl ConfigFiles {
    /// Reads and merges the config files of `sources`.
    ///
    /// A discovered file that does not exist is skipped; finding none is not an error here,
    /// as the image commands fall back to the providers' defaults.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Read`] when a file cannot be read for another reason, or the file
    /// `--config` names cannot be read at all, [`ConfigError::Parse`] when a file is not valid
    /// TOML of the config's shape, and [`ConfigError::TartHome`] when a relative tart home
    /// cannot be resolved.
    pub fn read(sources: Sources) -> Result<Self, ConfigError> {
        let (searched, required) = match sources {
            Sources::File(path) => (vec![path], true),
            Sources::Discovered(paths) => (paths, false),
        };
        let mut read = Vec::new();
        let mut merged = Layer::default();
        for path in &searched {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(err) if !required && err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(ConfigError::Read {
                        path: path.clone(),
                        source,
                    });
                }
            };
            merged.overlay(Layer::parse(path, &text)?);
            read.push(path.clone());
        }
        Ok(Self {
            read,
            searched,
            merged,
        })
    }

    /// Returns the files read, lowest precedence first.
    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.read
    }

    /// Returns where `provider` keeps its VMs: the incus storage pool or tart's home, taking
    /// tart's home from `host` when no file names one, or `None` for the provider's default.
    #[must_use]
    pub fn location(&self, provider: ProviderKind, host: &HostResources) -> Option<String> {
        match provider {
            ProviderKind::Incus => self.merged.incus_storage_pool.clone(),
            ProviderKind::Tart => self
                .merged
                .tart_home
                .clone()
                .or_else(|| host.tart_home.clone()),
        }
    }

    /// Returns the merged config, taking unset budgets and tart's home from `host`, and checks
    /// the runner that wins each label.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::NoConfigFile`] when no file was read,
    /// [`ConfigError::NoRunners`] when no file defines a runner, and
    /// [`ConfigError::InvalidLabel`], [`ConfigError::DuplicateLabel`],
    /// [`ConfigError::NoRepositories`] or [`ConfigError::DiskOnTart`] for a winning runner.
    pub fn config(self, host: &HostResources) -> Result<Config, ConfigError> {
        if self.read.is_empty() {
            return Err(ConfigError::NoConfigFile {
                searched: self.searched,
            });
        }
        let incus_storage_pool = self.location(ProviderKind::Incus, host);
        let tart_home = self.location(ProviderKind::Tart, host);
        let Layer {
            cpu_budget,
            memory_budget,
            other_runners_grace_secs,
            runners,
            ..
        } = self.merged;
        if runners.is_empty() {
            return Err(ConfigError::NoRunners);
        }
        let runners = runners
            .into_iter()
            .map(Definition::into_kind)
            .collect::<Result<_, _>>()?;
        Ok(Config {
            cpu_budget: cpu_budget.unwrap_or(host.cpus),
            memory_budget: memory_budget.unwrap_or(host.memory),
            incus_storage_pool,
            tart_home,
            other_runners_grace: other_runners_grace_secs
                .filter(|&secs| secs > 0)
                .map(Duration::from_secs),
            runners,
        })
    }
}

impl Layer {
    /// Parses `text`, the config file at `path`.
    fn parse(path: &Path, text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        let tart_home = raw
            .tart
            .home
            .map(|home| absolute_tart_home(path, home))
            .transpose()?;
        let mut runners: Vec<Definition> = Vec::new();
        for runner in raw.runners {
            let label = label_text(
                runner.name.as_deref(),
                &runner.image,
                runner.cpus,
                runner.memory,
            );
            match runners
                .iter_mut()
                .find(|definition| definition.label == label)
            {
                Some(definition) => definition.runners.push(runner),
                None => runners.push(Definition {
                    label,
                    path: path.to_owned(),
                    runners: vec![runner],
                }),
            }
        }
        Ok(Self {
            cpu_budget: raw.cpu_budget,
            memory_budget: raw.memory_budget,
            incus_storage_pool: raw.incus.storage_pool,
            tart_home,
            other_runners_grace_secs: raw.other_runners_grace_secs,
            runners,
        })
    }

    /// Lays `nearer`, the settings of a file of higher precedence, over these.
    fn overlay(&mut self, nearer: Self) {
        let Self {
            cpu_budget,
            memory_budget,
            incus_storage_pool,
            tart_home,
            other_runners_grace_secs,
            runners,
        } = nearer;
        self.cpu_budget = cpu_budget.or(self.cpu_budget);
        self.memory_budget = memory_budget.or(self.memory_budget);
        self.incus_storage_pool = incus_storage_pool.or(self.incus_storage_pool.take());
        self.tart_home = tart_home.or(self.tart_home.take());
        self.other_runners_grace_secs = other_runners_grace_secs.or(self.other_runners_grace_secs);
        for definition in runners {
            match self
                .runners
                .iter_mut()
                .find(|farther| farther.label == definition.label)
            {
                Some(farther) => *farther = definition,
                None => self.runners.push(definition),
            }
        }
    }
}

impl Definition {
    /// Checks the winning definition of a label and returns its runner kind.
    fn into_kind(self) -> Result<RunnerKind, ConfigError> {
        let Self {
            label,
            path,
            runners,
        } = self;
        let label = checked_label(label).map_err(|label| ConfigError::InvalidLabel {
            label,
            path: path.clone(),
        })?;
        // Derived labels are lowercase, so this also catches labels that GitHub, which
        // compares labels case-insensitively, would treat as equal.
        let Ok([runner]) = <[RawRunner; 1]>::try_from(runners) else {
            return Err(ConfigError::DuplicateLabel { label, path });
        };
        let RawRunner {
            repositories,
            provider,
            image,
            name: _,
            cpus,
            memory,
            disk,
            public_repositories,
        } = runner;
        if repositories.is_empty() {
            return Err(ConfigError::NoRepositories { label, path });
        }
        if provider == ProviderKind::Tart && disk.is_some() {
            return Err(ConfigError::DiskOnTart { label, path });
        }
        Ok(RunnerKind {
            repositories,
            provider,
            image,
            label,
            cpus,
            memory,
            disk,
            public_repositories,
        })
    }
}

impl Config {
    /// Parses and validates `text` as the only config file, taking unset budgets from `host`.
    #[cfg(test)]
    pub(crate) fn parse(text: &str, host: &HostResources) -> Result<Self, ConfigError> {
        let path = PathBuf::from(CONFIG_FILE);
        ConfigFiles {
            merged: Layer::parse(&path, text)?,
            read: vec![path.clone()],
            searched: vec![path],
        }
        .config(host)
    }

    /// Returns the runner kind with the label `label`, if the config has one.
    #[must_use]
    pub fn kind(&self, label: &str) -> Option<&RunnerKind> {
        self.runners
            .iter()
            .find(|kind| kind.label.as_str() == label)
    }

    /// Returns where `provider` keeps its VMs: the incus storage pool or tart's home, or `None`
    /// for the provider's default.
    #[must_use]
    pub fn location(&self, provider: ProviderKind) -> Option<&str> {
        match provider {
            ProviderKind::Incus => self.incus_storage_pool.as_deref(),
            ProviderKind::Tart => self.tart_home.as_deref(),
        }
    }
}

/// Returns `home` as an absolute path, a relative one being relative to the directory of the
/// config file at `path`.
fn absolute_tart_home(path: &Path, home: String) -> Result<String, ConfigError> {
    if Path::new(&home).is_absolute() {
        return Ok(home);
    }
    let directory = path.parent().unwrap_or(Path::new(""));
    std::path::absolute(directory.join(&home))
        .ok()
        .and_then(|home| home.into_os_string().into_string().ok())
        .ok_or_else(|| ConfigError::TartHome {
            path: path.to_owned(),
            home,
        })
}

/// Derives `<name>-<cpus>c-<memory in whole GiB>g` in lowercase, where the name defaults to the
/// last path part of the image without its tag and without the prefix `gh-runner-`.
///
/// The prefix stands in for the path `gh-runner/` of the incus recipes' images, as a tart VM
/// name cannot hold a `/`.
fn label_text(name: Option<&str>, image: &str, cpus: NonZeroU32, memory: Size) -> String {
    let name = name.unwrap_or_else(|| {
        let last_part = image.rsplit('/').next().unwrap_or(image);
        let untagged = last_part.split(':').next().unwrap_or(last_part);
        untagged
            .strip_prefix("gh-runner-")
            .filter(|rest| !rest.is_empty())
            .unwrap_or(untagged)
    });
    format!("{name}-{cpus}c-{}g", memory.whole_gib()).to_lowercase()
}

/// Returns `label` as a [`Label`], or gives it back when it is not a hostname part.
fn checked_label(label: String) -> Result<Label, String> {
    let valid = label.len() <= Label::MAX_LEN
        && !label.starts_with('-')
        && label.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });
    if valid { Ok(Label(label)) } else { Err(label) }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, ConfigError, ConfigFiles, HostResources, Label, ProviderKind, RepositoryName,
        RepositoryPattern, Size, Sources, candidates, label_text,
    };
    use googletest::prelude::*;
    use indoc::{formatdoc, indoc};
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};

    fn host() -> HostResources {
        HostResources {
            cpus: NonZeroU32::new(64).unwrap(),
            memory: "128GiB".parse().unwrap(),
            tart_home: None,
        }
    }

    /// Returns `path` as the absolute path of this platform, as a configured tart home becomes.
    fn native(path: &str) -> String {
        std::path::absolute(path)
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap()
    }

    fn parse(text: &str) -> std::result::Result<Config, ConfigError> {
        Config::parse(text, &host())
    }

    #[test]
    fn sizes_parse_binary_and_decimal_units() {
        assert_eq!("16GiB".parse::<Size>().unwrap().bytes(), 16 << 30);
        assert_eq!("512MiB".parse::<Size>().unwrap().bytes(), 512 << 20);
        assert_eq!("2GB".parse::<Size>().unwrap().bytes(), 2_000_000_000);
        assert_eq!("300MB".parse::<Size>().unwrap().bytes(), 300_000_000);
        assert_eq!(" 4 GiB ".parse::<Size>().unwrap().bytes(), 4 << 30);
    }

    #[test]
    fn sizes_reject_missing_or_unknown_units_and_overflow() {
        for input in [
            "16",
            "GiB",
            "16gib",
            "16 KiB",
            "1.5GiB",
            "-1GiB",
            "",
            "99999999999999GiB",
        ] {
            assert!(input.parse::<Size>().is_err(), "{input:?} parsed");
        }
    }

    /// A full config parses, and each runner's label derives from its name or its image.
    #[test]
    fn full_config_parses() {
        let config = parse(indoc! {r#"
            cpu_budget = 48
            memory_budget = "20GiB"

            [incus]
            storage_pool = "gh-runner"

            [tart]
            home = "/Volumes/SSD/tart"

            [[runners]]
            repositories = ["romnn/gh-runner", "romnn/*"]
            provider = "incus"
            image = "gh-runner/ubuntu22"
            cpus = 32
            memory = "16GiB"
            disk = "300GiB"

            [[runners]]
            repositories = ["*"]
            provider = "tart"
            image = "ghcr.io/cirruslabs/macos-sequoia-xcode:latest"
            name = "MacOS15"
            cpus = 4
            memory = "8GiB"
        "#})
        .unwrap();

        assert_that!(
            config.runners[0].repositories,
            elements_are![
                eq(&RepositoryPattern::Exact(
                    "romnn/gh-runner".parse().unwrap()
                )),
                eq(&RepositoryPattern::Owner("romnn".to_owned())),
            ]
        );
        assert_that!(
            config.runners[1].repositories,
            elements_are![eq(&RepositoryPattern::Any)]
        );
        assert_eq!(config.cpu_budget.get(), 48);
        assert_eq!(config.memory_budget.whole_gib(), 20);
        assert_eq!(config.location(ProviderKind::Incus), Some("gh-runner"));
        // A rooted path without a drive gets the current one on Windows.
        assert_eq!(
            config.location(ProviderKind::Tart),
            Some(native("/Volumes/SSD/tart").as_str())
        );

        let labels: Vec<&str> = config
            .runners
            .iter()
            .map(|runner| runner.label.as_str())
            .collect();
        assert_that!(
            labels,
            elements_are![eq(&"ubuntu22-32c-16g"), eq(&"macos15-4c-8g")]
        );
        assert_eq!(config.runners[0].disk.map(Size::whole_gib), Some(300));
    }

    #[test]
    fn default_name_strips_path_and_tag() {
        let config = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "tart"
            image = "ghcr.io/cirruslabs/macos-sequoia-base:latest"
            cpus = 4
            memory = "8GiB"
        "#})
        .unwrap();
        assert_eq!(config.runners[0].label.as_str(), "macos-sequoia-base-4c-8g");
    }

    /// The prefix `gh-runner-` of the tart recipe's VM goes, like the path `gh-runner/` of the
    /// incus recipes' images.
    #[test]
    fn default_name_strips_the_gh_runner_prefix() {
        let memory: Size = "8GiB".parse().unwrap();
        let label = |image| label_text(None, image, NonZeroU32::new(4).unwrap(), memory);
        assert_eq!(label("gh-runner-macos-sequoia"), "macos-sequoia-4c-8g");
        assert_eq!(label("gh-runner/ubuntu22"), "ubuntu22-4c-8g");
        assert_eq!(label("gh-runner-"), "gh-runner--4c-8g");
        assert_eq!(label("my-gh-runner-image"), "my-gh-runner-image-4c-8g");
    }

    /// Unset budgets default to the host's CPUs and memory, and unset locations to the
    /// providers' defaults.
    #[test]
    fn budgets_and_locations_default() {
        let config = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "ubuntu22"
            cpus = 2
            memory = "1536MiB"
        "#})
        .unwrap();
        assert_eq!(config.cpu_budget, host().cpus);
        assert_eq!(config.memory_budget, host().memory);
        assert_eq!(config.location(ProviderKind::Incus), None);
        assert_eq!(config.location(ProviderKind::Tart), None);
        // Memory rounds down to whole GiB in the label.
        assert_eq!(config.runners[0].label.as_str(), "ubuntu22-2c-1g");
    }

    #[test]
    fn unknown_keys_are_errors() {
        let top_level = parse(indoc! {"
            max_runners = 3
        "});
        assert_that!(top_level, err(matches_pattern!(ConfigError::Parse { .. })));

        let in_runner = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "ubuntu22"
            cpus = 2
            memory = "2GiB"
            labels = ["x"]
        "#});
        assert_that!(in_runner, err(matches_pattern!(ConfigError::Parse { .. })));

        let in_section = parse(indoc! {r#"
            [incus]
            project = "x"
        "#});
        assert_that!(in_section, err(matches_pattern!(ConfigError::Parse { .. })));
    }

    #[test]
    fn malformed_values_are_errors() {
        // A size without a unit, an unknown provider and zero CPUs all fail while parsing.
        for runner in [
            indoc! {r#"
                provider = "incus"
                image = "u"
                cpus = 2
                memory = "2048"
            "#},
            indoc! {r#"
                provider = "lxd"
                image = "u"
                cpus = 2
                memory = "2GiB"
            "#},
            indoc! {r#"
                provider = "incus"
                image = "u"
                cpus = 0
                memory = "2GiB"
            "#},
        ] {
            let text = formatdoc! {r#"
                [[runners]]
                repositories = ["o/r"]
                {runner}
            "#};
            assert_that!(
                parse(&text),
                err(matches_pattern!(ConfigError::Parse { .. })),
                "{text}"
            );
        }
    }

    #[test]
    fn repositories_and_runners_are_required() {
        assert_that!(parse(""), err(matches_pattern!(ConfigError::NoRunners)));
        let runner = indoc! {r#"
            provider = "incus"
            image = "u"
            cpus = 2
            memory = "2GiB"
        "#};
        assert_that!(
            parse(&formatdoc! {"
                [[runners]]
                {runner}
            "}),
            err(matches_pattern!(ConfigError::Parse { .. }))
        );
        assert_that!(
            parse(&formatdoc! {"
                [[runners]]
                repositories = []
                {runner}
            "}),
            err(matches_pattern!(ConfigError::NoRepositories { .. }))
        );
        // A top-level `repositories` list is an unknown key.
        assert_that!(
            parse(&formatdoc! {r#"
                repositories = ["o/r"]
                [[runners]]
                repositories = ["o/r"]
                {runner}
            "#}),
            err(matches_pattern!(ConfigError::Parse { .. }))
        );
    }

    /// Patterns are `*`, `owner/*` or `owner/name`, and match names without regard to case.
    #[test]
    fn repository_patterns_parse_and_match() {
        let repository: RepositoryName = "Romnn/Gh-Runner".parse().unwrap();
        for (pattern, matches) in [
            ("*", true),
            ("romnn/*", true),
            ("ROMNN/*", true),
            ("other/*", false),
            ("romnn/gh-runner", true),
            ("romnn/gh-runner-core", false),
        ] {
            let pattern: RepositoryPattern = pattern.parse().unwrap();
            assert_eq!(pattern.matches(&repository), matches, "{pattern:?}");
        }

        // Wildcards stand only for a whole owner-wide list or for everything.
        for invalid in [
            "",
            "romnn",
            "*/gh-runner",
            "romnn/gh-*",
            "r*/*",
            "romnn/a/b",
            "**",
        ] {
            assert_that!(
                invalid.parse::<RepositoryPattern>(),
                err(matches_pattern!(ConfigError::InvalidPattern { .. })),
                "{invalid:?}"
            );
        }
    }

    /// Labels compare case-insensitively, so names that differ only in case collide.
    #[test]
    fn duplicate_labels_are_errors() {
        let result = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "a/Ubuntu22"
            cpus = 2
            memory = "2GiB"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "b/ubuntu22"
            cpus = 2
            memory = "2GiB"
        "#});
        assert_that!(
            result,
            err(matches_pattern!(ConfigError::DuplicateLabel {
                label: eq(&Label("ubuntu22-2c-2g".to_owned())),
                ..
            }))
        );
    }

    #[test]
    fn labels_must_be_hostname_parts() {
        for name in ["ubuntu_22", "24.04", &"x".repeat(35)] {
            let text = formatdoc! {r#"
                [[runners]]
                repositories = ["o/r"]
                provider = "incus"
                image = "i"
                name = "{name}"
                cpus = 2
                memory = "2GiB"
            "#};
            assert_that!(
                parse(&text),
                err(matches_pattern!(ConfigError::InvalidLabel { .. }))
            );
        }
    }

    #[test]
    fn disk_is_an_error_for_tart() {
        let result = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "tart"
            image = "macos"
            cpus = 4
            memory = "8GiB"
            disk = "100GiB"
        "#});
        assert_that!(
            result,
            err(matches_pattern!(ConfigError::DiskOnTart { .. }))
        );
    }

    /// Writes `text` as the `gh-runner.toml` of `directory`, creating the directory.
    fn write_config(directory: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(directory).unwrap();
        let path = directory.join("gh-runner.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A runner of `name` with 2 CPUs and 4 GiB of memory, so its label is `<name>-2c-4g`.
    fn runner(name: &str, repository: &str) -> String {
        formatdoc! {r#"
            [[runners]]
            repositories = ["{repository}"]
            provider = "incus"
            image = "i"
            name = "{name}"
            cpus = 2
            memory = "4GiB"
        "#}
    }

    /// Discovery looks at the user's file first, then from the root down to the working
    /// directory, so the nearest file comes last and wins.
    #[test]
    fn discovery_goes_from_the_user_config_to_the_working_directory() {
        let file = |directory: &str| Path::new(directory).join("gh-runner.toml");
        assert_eq!(
            candidates(Some(Path::new("/home/u")), Path::new("/home/u/app")),
            [
                Path::new("/home/u/.config/gh-runner/gh-runner.toml").to_owned(),
                file("/"),
                file("/home"),
                file("/home/u"),
                file("/home/u/app"),
            ]
        );
        // Without a home, only the directories are looked at.
        assert_eq!(
            candidates(None, Path::new("/srv")),
            [file("/"), file("/srv")]
        );
    }

    /// Discovery skips a file that does not exist, but any other read error fails with the
    /// file's path, and a file `--config` names must exist.
    #[test]
    fn discovery_skips_only_missing_files() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing").join("gh-runner.toml");
        let found = write_config(&directory.path().join("app"), &runner("small", "o/*"));
        let files =
            ConfigFiles::read(Sources::Discovered(vec![missing.clone(), found.clone()])).unwrap();
        assert_eq!(files.paths(), [found]);

        // A directory in a file's place is not missing.
        let unreadable = directory.path().join("dir").join("gh-runner.toml");
        std::fs::create_dir_all(&unreadable).unwrap();
        assert_that!(
            ConfigFiles::read(Sources::Discovered(vec![unreadable.clone()])),
            err(matches_pattern!(ConfigError::Read {
                path: eq(&unreadable),
                ..
            }))
        );
        assert_that!(
            ConfigFiles::read(Sources::File(missing.clone())),
            err(matches_pattern!(ConfigError::Read {
                path: eq(&missing),
                ..
            }))
        );

        // Finding nothing is an error only for `up`, which needs runners.
        let nothing = ConfigFiles::read(Sources::Discovered(vec![missing.clone()])).unwrap();
        assert_that!(nothing.paths(), is_empty());
        assert_that!(
            nothing.config(&host()),
            err(matches_pattern!(ConfigError::NoConfigFile {
                searched: elements_are![eq(&missing)]
            }))
        );
    }

    /// A TOML error names its file.
    #[test]
    fn a_toml_error_names_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "cpu_budget = \"many\"\n");
        let err = ConfigFiles::read(Sources::File(path.clone())).unwrap_err();
        assert_that!(
            err,
            matches_pattern!(ConfigError::Parse {
                path: eq(&path),
                ..
            })
        );
        assert_that!(err.to_string(), contains_substring(path.to_str().unwrap()));
    }

    /// A nearer file's machine settings replace a farther one's key by key, and its runner
    /// replaces the farther one with the same label, in that runner's place.
    #[test]
    fn nearer_files_win_key_by_key_and_runner_by_label() {
        let directory = tempfile::tempdir().unwrap();
        // An absolute home on the temporary directory's drive, which a Windows checkout's
        // drive may differ from
        let near_home = directory.path().join("tart");
        let far = write_config(
            &directory.path().join("user"),
            &formatdoc! {r#"
                cpu_budget = 8
                memory_budget = "16GiB"
                [incus]
                storage_pool = "far"
                {}{}"#,
                runner("small", "o/*"),
                runner("big", "o/*")
            },
        );
        let near = write_config(
            &directory.path().join("app"),
            &formatdoc! {"
                cpu_budget = 4
                [tart]
                home = '{}'
                {}{}",
                near_home.display(),
                runner("small", "o/app"),
                runner("extra", "o/app")
            },
        );
        let config = ConfigFiles::read(Sources::Discovered(vec![far, near]))
            .unwrap()
            .config(&host())
            .unwrap();

        // The near file sets the CPU budget and tart's home; the far one the rest.
        assert_eq!(config.cpu_budget.get(), 4);
        assert_eq!(config.memory_budget.whole_gib(), 16);
        assert_eq!(config.location(ProviderKind::Incus), Some("far"));
        assert_eq!(config.location(ProviderKind::Tart), near_home.to_str());
        // `small` is the near file's, and keeps its place before `big`.
        let labels: Vec<&str> = config
            .runners
            .iter()
            .map(|kind| kind.label.as_str())
            .collect();
        assert_eq!(labels, ["small-2c-4g", "big-2c-4g", "extra-2c-4g"]);
        assert_that!(
            config.runners[0].repositories,
            elements_are![eq(&RepositoryPattern::Exact("o/app".parse().unwrap()))]
        );
    }

    /// A relative tart home is relative to the file that sets it, a nearer file without one
    /// keeps it, and with none set it is the host's; the image commands read it from files
    /// without runners.
    #[test]
    fn a_relative_tart_home_is_relative_to_its_file() {
        let host = HostResources {
            tart_home: Some("/Users/u/.tart".to_owned()),
            ..host()
        };
        let directory = tempfile::tempdir().unwrap();
        let far = write_config(
            &directory.path().join("far"),
            indoc! {r#"
                [tart]
                home = "vms"
            "#},
        );
        let near = write_config(&directory.path().join("near"), "cpu_budget = 8\n");
        let absolute = |path: PathBuf| std::path::absolute(path).unwrap().into_os_string();

        let files =
            ConfigFiles::read(Sources::Discovered(vec![far.clone(), near.clone()])).unwrap();
        assert_eq!(
            files.location(ProviderKind::Tart, &host).map(Into::into),
            Some(absolute(directory.path().join("far").join("vms")))
        );

        std::fs::write(
            &near,
            indoc! {r#"
                [tart]
                home = "other"
            "#},
        )
        .unwrap();
        let files = ConfigFiles::read(Sources::Discovered(vec![far.clone(), near])).unwrap();
        assert_eq!(
            files.location(ProviderKind::Tart, &host).map(Into::into),
            Some(absolute(directory.path().join("near").join("other")))
        );

        std::fs::write(&far, "cpu_budget = 8\n").unwrap();
        let files = ConfigFiles::read(Sources::File(far)).unwrap();
        assert_eq!(
            files.location(ProviderKind::Tart, &host).as_deref(),
            Some("/Users/u/.tart")
        );
        assert_eq!(files.location(ProviderKind::Incus, &host), None);
    }

    /// A runner is checked only where it wins its label, and only for `up`: a farther file's
    /// broken runners that a nearer file replaces are fine, and the image commands read the
    /// location keys of a file whose runners are broken.
    #[test]
    fn runners_are_checked_only_where_they_win_and_only_for_up() {
        let directory = tempfile::tempdir().unwrap();
        let broken = formatdoc! {r#"
            [tart]
            home = "vms"
            {}{}{}"#,
            runner("small", "o/*").replace(r#"["o/*"]"#, "[]"),
            runner("big", "o/*"),
            runner("big", "o/other")
        };
        let far = write_config(&directory.path().join("far"), &broken);
        let near = write_config(
            &directory.path().join("near"),
            &format!("{}{}", runner("small", "o/*"), runner("big", "o/*")),
        );

        let config = ConfigFiles::read(Sources::Discovered(vec![far.clone(), near]))
            .unwrap()
            .config(&host())
            .unwrap();
        let labels: Vec<&str> = config
            .runners
            .iter()
            .map(|kind| kind.label.as_str())
            .collect();
        assert_eq!(labels, ["small-2c-4g", "big-2c-4g"]);

        let alone = ConfigFiles::read(Sources::File(far)).unwrap();
        assert_eq!(
            alone.location(ProviderKind::Tart, &host()).map(Into::into),
            Some(
                std::path::absolute(directory.path().join("far").join("vms"))
                    .unwrap()
                    .into_os_string()
            )
        );
        assert_that!(
            alone.config(&host()),
            err(matches_pattern!(ConfigError::NoRepositories { .. }))
        );
    }
}
