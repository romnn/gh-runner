//! The `gh-runner.toml` configuration: parsing, defaults, validation and label derivation.

use serde::Deserialize;
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// A validated `gh-runner.toml`.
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
    /// The runner kinds, each with a label no other kind has.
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
    /// The file could not be read.
    #[error("failed to read config file {path}")]
    Read {
        /// The config file.
        path: PathBuf,
        /// The read error.
        #[source]
        source: std::io::Error,
    },
    /// The configured tart home cannot be made an absolute UTF-8 path.
    #[error("cannot resolve the tart home {home:?} to an absolute path")]
    TartHome {
        /// The home as configured.
        home: String,
    },
    /// The file is not valid TOML, has unknown keys, or has values of the wrong type.
    #[error("invalid config")]
    Parse(#[from] toml::de::Error),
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
    #[error("runner {label} has an empty `repositories` list")]
    NoRepositories {
        /// The runner's label.
        label: Label,
    },
    /// No runner kind is configured.
    #[error("the config has no [[runners]]")]
    NoRunners,
    /// A derived label is not a valid hostname part.
    #[error(
        "runner label {label:?} must be at most {max} characters of a-z, 0-9 and -; \
         set `name` on the runner",
        max = Label::MAX_LEN
    )]
    InvalidLabel {
        /// The derived label.
        label: String,
    },
    /// Two runner kinds derive the same label.
    #[error("two runners have the label {label}; give one of them a different `name`")]
    DuplicateLabel {
        /// The shared label.
        label: Label,
    },
    /// A runner kind needs more CPUs than the CPU budget.
    #[error("runner {label} needs {cpus} CPUs, more than the CPU budget of {budget}")]
    ExceedsCpuBudget {
        /// The runner's label.
        label: Label,
        /// The runner's CPUs.
        cpus: NonZeroU32,
        /// The CPU budget.
        budget: NonZeroU32,
    },
    /// A runner kind needs more memory than the memory budget.
    #[error("runner {label} needs {memory} of memory, more than the memory budget of {budget}")]
    ExceedsMemoryBudget {
        /// The runner's label.
        label: Label,
        /// The runner's memory.
        memory: Size,
        /// The memory budget.
        budget: Size,
    },
    /// A tart runner sets `disk`, which only incus supports.
    #[error("runner {label} sets `disk`, which only incus runners support")]
    DiskOnTart {
        /// The runner's label.
        label: Label,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    cpu_budget: Option<NonZeroU32>,
    memory_budget: Option<Size>,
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

#[derive(Deserialize)]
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

impl Config {
    /// Reads and validates the config file at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Read`] when the file cannot be read, [`ConfigError::TartHome`]
    /// when a relative tart home cannot be resolved, and the errors of [`Config::parse`]
    /// otherwise.
    pub fn load(path: &Path, host: HostResources) -> Result<Self, ConfigError> {
        let mut config = Self::parse(&read(path)?, host)?;
        config.tart_home = config
            .tart_home
            .map(|home| absolute_tart_home(path, home))
            .transpose()?;
        Ok(config)
    }

    /// Parses and validates a config, taking unset budgets from `host`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Parse`] for invalid TOML, unknown keys and malformed values, and
    /// another [`ConfigError`] variant when the config parses but does not describe a valid setup.
    pub fn parse(text: &str, host: HostResources) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text)?;

        if raw.runners.is_empty() {
            return Err(ConfigError::NoRunners);
        }
        let cpu_budget = raw.cpu_budget.unwrap_or(host.cpus);
        let memory_budget = raw.memory_budget.unwrap_or(host.memory);
        let mut seen_labels = HashSet::new();
        let mut runners = Vec::with_capacity(raw.runners.len());
        for runner in raw.runners {
            let label = derive_label(
                runner.name.as_deref(),
                &runner.image,
                runner.cpus,
                runner.memory,
            )?;
            // Derived labels are lowercase, so this also catches labels that GitHub, which
            // compares labels case-insensitively, would treat as equal.
            if !seen_labels.insert(label.clone()) {
                return Err(ConfigError::DuplicateLabel { label });
            }
            if runner.repositories.is_empty() {
                return Err(ConfigError::NoRepositories { label });
            }
            if runner.cpus > cpu_budget {
                return Err(ConfigError::ExceedsCpuBudget {
                    label,
                    cpus: runner.cpus,
                    budget: cpu_budget,
                });
            }
            if runner.memory > memory_budget {
                return Err(ConfigError::ExceedsMemoryBudget {
                    label,
                    memory: runner.memory,
                    budget: memory_budget,
                });
            }
            if runner.provider == ProviderKind::Tart && runner.disk.is_some() {
                return Err(ConfigError::DiskOnTart { label });
            }
            runners.push(RunnerKind {
                repositories: runner.repositories,
                provider: runner.provider,
                image: runner.image,
                label,
                cpus: runner.cpus,
                memory: runner.memory,
                disk: runner.disk,
                public_repositories: runner.public_repositories,
            });
        }

        Ok(Self {
            cpu_budget,
            memory_budget,
            incus_storage_pool: raw.incus.storage_pool,
            tart_home: raw.tart.home.or(host.tart_home),
            runners,
        })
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

/// Reads only tart's home from the config file at `path`, which needs no runners for it, or
/// takes it from `host` when the file names none.
///
/// # Errors
///
/// Returns [`ConfigError::Read`] when the file cannot be read, [`ConfigError::Parse`] for
/// invalid TOML or a malformed `[tart]` table, and [`ConfigError::TartHome`] when a relative
/// tart home cannot be resolved.
pub fn load_tart_home(path: &Path, host: HostResources) -> Result<Option<String>, ConfigError> {
    /// The `[tart]` table, among keys this ignores.
    #[derive(Deserialize)]
    struct RawTartOnly {
        #[serde(default)]
        tart: RawTart,
    }
    let raw: RawTartOnly = toml::from_str(&read(path)?)?;
    match raw.tart.home {
        Some(home) => absolute_tart_home(path, home).map(Some),
        None => Ok(host.tart_home),
    }
}

fn read(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })
}

/// Returns `home` as an absolute path, a relative one being relative to the config file at
/// `path`.
fn absolute_tart_home(path: &Path, home: String) -> Result<String, ConfigError> {
    if Path::new(&home).is_absolute() {
        return Ok(home);
    }
    let directory = path.parent().unwrap_or(Path::new(""));
    std::path::absolute(directory.join(&home))
        .ok()
        .and_then(|home| home.into_os_string().into_string().ok())
        .ok_or(ConfigError::TartHome { home })
}

/// Derives `<name>-<cpus>c-<memory in whole GiB>g`, where the name defaults to the last path
/// part of the image without its tag.
fn derive_label(
    name: Option<&str>,
    image: &str,
    cpus: NonZeroU32,
    memory: Size,
) -> Result<Label, ConfigError> {
    let name = name.unwrap_or_else(|| {
        let last_part = image.rsplit('/').next().unwrap_or(image);
        last_part.split(':').next().unwrap_or(last_part)
    });
    let label = format!("{name}-{cpus}c-{}g", memory.whole_gib()).to_lowercase();
    let valid = label.len() <= Label::MAX_LEN
        && !label.starts_with('-')
        && label.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });
    if valid {
        Ok(Label(label))
    } else {
        Err(ConfigError::InvalidLabel { label })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, ConfigError, HostResources, Label, ProviderKind, RepositoryName, RepositoryPattern,
        Size, load_tart_home,
    };
    use googletest::prelude::*;
    use indoc::indoc;
    use std::num::NonZeroU32;

    fn host() -> HostResources {
        HostResources {
            cpus: NonZeroU32::new(64).unwrap(),
            memory: "128GiB".parse().unwrap(),
            tart_home: None,
        }
    }

    fn parse(text: &str) -> std::result::Result<Config, ConfigError> {
        Config::parse(text, host())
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
        assert_eq!(
            config.location(ProviderKind::Tart),
            Some("/Volumes/SSD/tart")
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
        assert_that!(top_level, err(matches_pattern!(ConfigError::Parse(_))));

        let in_runner = parse(indoc! {r#"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "ubuntu22"
            cpus = 2
            memory = "2GiB"
            labels = ["x"]
        "#});
        assert_that!(in_runner, err(matches_pattern!(ConfigError::Parse(_))));

        let in_section = parse(indoc! {r#"
            [incus]
            project = "x"
        "#});
        assert_that!(in_section, err(matches_pattern!(ConfigError::Parse(_))));
    }

    #[test]
    fn malformed_values_are_errors() {
        // A size without a unit, an unknown provider and zero CPUs all fail while parsing.
        for runner in [
            r#"provider = "incus""#.to_owned() + "\nimage = \"u\"\ncpus = 2\nmemory = \"2048\"",
            r#"provider = "lxd""#.to_owned() + "\nimage = \"u\"\ncpus = 2\nmemory = \"2GiB\"",
            r#"provider = "incus""#.to_owned() + "\nimage = \"u\"\ncpus = 0\nmemory = \"2GiB\"",
        ] {
            let text = format!("[[runners]]\nrepositories = [\"o/r\"]\n{runner}\n");
            assert_that!(
                parse(&text),
                err(matches_pattern!(ConfigError::Parse(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn repositories_and_runners_are_required() {
        assert_that!(parse(""), err(matches_pattern!(ConfigError::NoRunners)));
        let runner = "provider = \"incus\"\nimage = \"u\"\ncpus = 2\nmemory = \"2GiB\"";
        assert_that!(
            parse(&format!("[[runners]]\n{runner}\n")),
            err(matches_pattern!(ConfigError::Parse(_)))
        );
        assert_that!(
            parse(&format!("[[runners]]\nrepositories = []\n{runner}\n")),
            err(matches_pattern!(ConfigError::NoRepositories { .. }))
        );
        // A top-level `repositories` list is an unknown key.
        assert_that!(
            parse(&format!(
                "repositories = [\"o/r\"]\n[[runners]]\nrepositories = [\"o/r\"]\n{runner}\n"
            )),
            err(matches_pattern!(ConfigError::Parse(_)))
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
                label: eq(&Label("ubuntu22-2c-2g".to_owned()))
            }))
        );
    }

    #[test]
    fn labels_must_be_hostname_parts() {
        for name in ["ubuntu_22", "24.04", &"x".repeat(35)] {
            let text = format!(
                "[[runners]]\nrepositories = [\"o/r\"]\nprovider = \"incus\"\nimage = \"i\"\n\
                 name = \"{name}\"\ncpus = 2\nmemory = \"2GiB\"\n"
            );
            assert_that!(
                parse(&text),
                err(matches_pattern!(ConfigError::InvalidLabel { .. }))
            );
        }
    }

    /// Every runner must fit both budgets on its own.
    #[test]
    fn runners_must_fit_the_budgets() {
        let too_many_cpus = parse(indoc! {r#"
            cpu_budget = 8
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "u"
            cpus = 16
            memory = "2GiB"
        "#});
        assert_that!(
            too_many_cpus,
            err(matches_pattern!(ConfigError::ExceedsCpuBudget { .. }))
        );

        let too_much_memory = parse(indoc! {r#"
            memory_budget = "8GiB"
            [[runners]]
            repositories = ["o/r"]
            provider = "incus"
            image = "u"
            cpus = 2
            memory = "16GiB"
        "#});
        assert_that!(
            too_much_memory,
            err(matches_pattern!(ConfigError::ExceedsMemoryBudget { .. }))
        );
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

    /// An unset tart home is the host's, and a relative one is relative to the config file,
    /// so cleanup records always name an absolute home.
    #[test]
    fn tart_home_is_absolute() {
        let runner = "[[runners]]\nrepositories = [\"o/r\"]\nprovider = \"tart\"\nimage = \"macos\"\ncpus = 4\n\
             memory = \"8GiB\"\n";
        let host = HostResources {
            tart_home: Some("/Users/u/.tart".to_owned()),
            ..host()
        };
        let unset = Config::parse(runner, host.clone()).unwrap();
        assert_eq!(unset.location(ProviderKind::Tart), Some("/Users/u/.tart"));

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gh-runner.toml");
        std::fs::write(&path, format!("[tart]\nhome = \"vms\"\n{runner}")).unwrap();
        let relative = Config::load(&path, host).unwrap();
        let expected = std::path::absolute(directory.path().join("vms")).unwrap();
        assert_eq!(relative.location(ProviderKind::Tart), expected.to_str());
    }

    /// `gh-runner image ls` reads tart's home from a config of only a `[tart]` table, or from
    /// the host when the config names none.
    #[test]
    fn the_tart_home_alone_needs_no_runners() {
        let host = HostResources {
            tart_home: Some("/Users/u/.tart".to_owned()),
            ..host()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gh-runner.toml");

        std::fs::write(&path, "[tart]\nhome = \"vms\"\n").unwrap();
        let expected = std::path::absolute(directory.path().join("vms")).unwrap();
        assert_eq!(
            load_tart_home(&path, host.clone()).unwrap().as_deref(),
            expected.to_str()
        );

        std::fs::write(&path, "cpu_budget = 8\n").unwrap();
        assert_eq!(
            load_tart_home(&path, host).unwrap().as_deref(),
            Some("/Users/u/.tart")
        );
    }
}
