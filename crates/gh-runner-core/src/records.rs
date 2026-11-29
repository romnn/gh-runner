//! The data directory and the runtime directory with their locks, the installation's owner id,
//! and the cleanup records that let a later start delete whatever a run left behind: the
//! locations of its VMs, and the runner registrations.

use crate::config::ProviderKind;
use crate::github::Repository;
use crate::provider::{Location, Owner};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// A VM gh-runner 0.1 created or was about to create, which it recorded before creating it.
///
/// Later versions find their VMs by listing [`LocationRecord`]s instead, so they only remove
/// these records once the VM is deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VmRecord {
    pub(crate) name: String,
    pub(crate) provider: ProviderKind,
    /// Where the provider kept the VM, as the config named it.
    pub(crate) location: Option<String>,
}

/// A location a run creates VMs in, recorded before the first VM there is created.
///
/// Every later start lists it for this installation's VMs; an empty listing does not remove
/// it, as a VM whose creation was still under way can appear there later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocationRecord {
    pub(crate) provider: ProviderKind,
    pub(crate) location: Location,
}

/// A runner registration gh-runner requested and still has to delete.
///
/// It is written before the registration request is sent and removed once GitHub confirms
/// the runner is gone, or once it is certain the request created none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegistrationRecord {
    /// The repository by id, which cleanup uses, and by name, for messages.
    pub(crate) repository: Repository,
    /// The runner's exact name.
    pub(crate) name: String,
    /// The runner's id, once the registration request returned it.
    pub(crate) runner_id: Option<u64>,
    /// When the registration was requested, in seconds since the Unix epoch.
    pub(crate) requested_at: u64,
    /// The label of the runner's kind; records written before it existed have none.
    #[serde(default)]
    pub(crate) label: Option<String>,
    /// Whether the runner's kind listed the repository as a public one it may serve when the
    /// registration was requested.
    /// A public repository's record counts as consented only with this and the current
    /// config's consent.
    #[serde(default)]
    pub(crate) public_consent: bool,
}

/// Everything the records file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    vms: Vec<VmRecord>,
    registrations: Vec<RegistrationRecord>,
    /// Absent in the records of gh-runner 0.1.
    #[serde(default)]
    locations: Vec<LocationRecord>,
}

/// The cleanup records, kept in memory and in a JSON file that every change rewrites.
#[derive(Debug)]
pub(crate) struct Records {
    path: PathBuf,
    state: Mutex<State>,
}

/// The data or runtime directory could not be prepared or locked, or the records read or
/// written.
#[derive(Debug, thiserror::Error)]
pub enum RecordsError {
    /// Neither the state nor the data directory of this platform is known.
    #[error("cannot find a data directory for gh-runner")]
    NoDataDirectory,
    /// A file or directory operation failed.
    #[error("failed to access {path}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// Another `gh-runner up` holds the lock.
    #[error("another `gh-runner up` is running on this machine (it holds {path})")]
    Locked {
        /// The locked directory or file.
        path: PathBuf,
    },
    /// The runtime directory exists but is not a directory that only this user may enter.
    #[error(
        "{path} is not a directory of this user that only this user may enter; remove it, then start again"
    )]
    UnsafeRuntimeDirectory {
        /// The runtime directory.
        path: PathBuf,
    },
    /// The owner file does not hold an owner id.
    #[error(
        "{path} does not hold a gh-runner owner id; restore it, or delete it and the VMs it \
         owned, then start again"
    )]
    InvalidOwner {
        /// The owner file.
        path: PathBuf,
    },
    /// The records file is not valid JSON of the expected shape.
    #[error(
        "the cleanup records in {path} are corrupt; delete the VMs and runners they name, then the file"
    )]
    Corrupt {
        /// The records file.
        path: PathBuf,
        /// The parse error.
        #[source]
        source: serde_json::Error,
    },
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> RecordsError + '_ {
    move |source| RecordsError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Returns gh-runner's data directory, creating it if needed.
///
/// It is `$XDG_STATE_HOME/gh-runner` (by default `~/.local/state/gh-runner`) on Linux,
/// `~/Library/Application Support/gh-runner` on macOS, and `%LOCALAPPDATA%\gh-runner` on
/// Windows.
///
/// # Errors
///
/// Returns [`RecordsError::NoDataDirectory`] when the platform names no such directory, and
/// [`RecordsError::Io`] when it cannot be created.
pub fn data_directory() -> Result<PathBuf, RecordsError> {
    let base = dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .ok_or(RecordsError::NoDataDirectory)?;
    let directory = base.join("gh-runner");
    std::fs::create_dir_all(&directory).map_err(io_error(&directory))?;
    Ok(directory)
}

/// Returns the directory of the running `gh-runner up`'s lock and of the socket `gh-runner ps`
/// reads, creating it.
///
/// It is `gh-runner-<effective user id>` in the sticky system temporary directory,
/// `/tmp`, or `/private/tmp` on macOS, whose entries no other user may rename or remove.
/// A directory already there is used only when it is a real directory, not a link, that this
/// user owns and only this user may enter, so no other user can reach the socket or swap the
/// directory.
///
/// # Errors
///
/// Returns [`RecordsError::UnsafeRuntimeDirectory`] when the directory exists but is not such
/// a directory, and [`RecordsError::Io`] when it cannot be created or inspected.
#[cfg(unix)]
pub(crate) fn runtime_directory() -> Result<PathBuf, RecordsError> {
    let temporary = if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    };
    runtime_directory_in(Path::new(temporary))
}

/// Returns the runtime directory of this user in `temporary`, as [`runtime_directory`] does.
#[cfg(unix)]
fn runtime_directory_in(temporary: &Path) -> Result<PathBuf, RecordsError> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    let uid = rustix::process::geteuid().as_raw();
    let path = temporary.join(format!("gh-runner-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(source) => return Err(RecordsError::Io { path, source }),
    }
    // The checks apply to a directory just created too, as a umask can narrow its mode.
    let metadata = std::fs::symlink_metadata(&path).map_err(io_error(&path))?;
    if metadata.file_type().is_dir() && metadata.uid() == uid && metadata.mode() & 0o777 == 0o700 {
        Ok(path)
    } else {
        Err(RecordsError::UnsafeRuntimeDirectory { path })
    }
}

/// Takes the lock that keeps two `gh-runner up` runs on one data directory apart, on the file
/// `lock` in it, so its cleanup records have one writer.
///
/// The lock lasts as long as the returned file is open.
pub(crate) fn lock(data_directory: &Path) -> Result<File, RecordsError> {
    let path = data_directory.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(io_error(&path))?;
    try_lock(file, path)
}

/// Takes the lock on `runtime_directory` that keeps two `gh-runner up` runs of one user from
/// serving its socket at once.
///
/// The lock is on the directory itself, not on a file in it: a cleaner of old temporary files,
/// such as systemd-tmpfiles, leaves a locked directory alone, and macOS removes old regular
/// files but no directory that still holds the socket.
/// The lock lasts as long as the returned file is open.
#[cfg(unix)]
pub(crate) fn lock_runtime(runtime_directory: &Path) -> Result<File, RecordsError> {
    let file = File::open(runtime_directory).map_err(io_error(runtime_directory))?;
    try_lock(file, runtime_directory.to_owned())
}

fn try_lock(file: File, path: PathBuf) -> Result<File, RecordsError> {
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(RecordsError::Locked { path }),
        Err(std::fs::TryLockError::Error(source)) => Err(RecordsError::Io { path, source }),
    }
}

/// Returns this installation's owner, from the file `owner` in `data_directory`, which it
/// creates with a new owner when it is missing.
///
/// The caller holds the data directory's [`lock`], so no other run creates the file at once.
pub(crate) fn owner(data_directory: &Path) -> Result<Owner, RecordsError> {
    let path = data_directory.join("owner");
    match std::fs::read_to_string(&path) {
        Ok(id) => Owner::parse(id.trim()).ok_or(RecordsError::InvalidOwner { path }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let owner = Owner::generate();
            write_durably(&path, owner.as_str().as_bytes())?;
            Ok(owner)
        }
        Err(source) => Err(RecordsError::Io { path, source }),
    }
}

/// Writes `contents` to a temporary file, flushes it to disk, renames it over `path` and
/// flushes the directory, so neither a crash nor a power loss leaves a half-written or missing
/// file.
fn write_durably(path: &Path, contents: &[u8]) -> Result<(), RecordsError> {
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary).map_err(io_error(&temporary))?;
    file.write_all(contents).map_err(io_error(&temporary))?;
    file.sync_all().map_err(io_error(&temporary))?;
    std::fs::rename(&temporary, path).map_err(io_error(path))?;
    // Flushing the directory makes the rename durable; the standard library offers no way to do
    // that on Windows.
    #[cfg(unix)]
    {
        let directory = path.parent().unwrap_or(Path::new("."));
        File::open(directory)
            .and_then(|directory| directory.sync_all())
            .map_err(io_error(directory))?;
    }
    Ok(())
}

impl Records {
    /// Loads the records file in `data_directory`; a missing file holds no records.
    pub(crate) fn load(data_directory: &Path) -> Result<Self, RecordsError> {
        let path = data_directory.join("records.json");
        let state = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|source| RecordsError::Corrupt {
                    path: path.clone(),
                    source,
                })?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(source) => return Err(RecordsError::Io { path, source }),
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    /// Returns the records file.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn vms(&self) -> Vec<VmRecord> {
        self.state.lock().vms.clone()
    }

    pub(crate) fn registrations(&self) -> Vec<RegistrationRecord> {
        self.state.lock().registrations.clone()
    }

    pub(crate) fn registration_count(&self) -> usize {
        self.state.lock().registrations.len()
    }

    pub(crate) fn locations(&self) -> Vec<LocationRecord> {
        self.state.lock().locations.clone()
    }

    pub(crate) fn registration(&self, name: &str) -> Option<RegistrationRecord> {
        self.state
            .lock()
            .registrations
            .iter()
            .find(|registration| registration.name == name)
            .cloned()
    }

    /// Adds `vm`, as gh-runner 0.1 did before creating it.
    #[cfg(test)]
    pub(crate) fn add_vm(&self, vm: VmRecord) -> Result<(), RecordsError> {
        self.change(|state| state.vms.push(vm))
    }

    /// Adds `location` unless it is recorded already, and saves it to disk before returning, so
    /// a VM may be created there.
    pub(crate) fn add_location(&self, location: &LocationRecord) -> Result<(), RecordsError> {
        if self.state.lock().locations.contains(location) {
            return Ok(());
        }
        self.change(|state| {
            if !state.locations.contains(location) {
                state.locations.push(location.clone());
            }
        })
    }

    pub(crate) fn remove_vm(&self, name: &str) -> Result<(), RecordsError> {
        self.change(|state| state.vms.retain(|vm| vm.name != name))
    }

    /// Adds `registration` and saves it to disk before returning, so the request may be sent.
    pub(crate) fn add_registration(
        &self,
        registration: RegistrationRecord,
    ) -> Result<(), RecordsError> {
        self.change(|state| state.registrations.push(registration))
    }

    pub(crate) fn set_runner_id(&self, name: &str, runner_id: u64) -> Result<(), RecordsError> {
        self.change(|state| {
            for registration in state
                .registrations
                .iter_mut()
                .filter(|registration| registration.name == name)
            {
                registration.runner_id = Some(runner_id);
            }
        })
    }

    pub(crate) fn remove_registration(&self, name: &str) -> Result<(), RecordsError> {
        self.change(|state| {
            state
                .registrations
                .retain(|registration| registration.name != name);
        })
    }

    /// Applies `change` and saves the result; the records in memory change only once the
    /// file on disk has.
    fn change(&self, change: impl FnOnce(&mut State)) -> Result<(), RecordsError> {
        let mut state = self.state.lock();
        let mut changed = state.clone();
        change(&mut changed);
        self.save(&changed)?;
        *state = changed;
        Ok(())
    }

    /// Writes the records durably, as [`write_durably`] does.
    fn save(&self, state: &State) -> Result<(), RecordsError> {
        let json = serde_json::to_vec_pretty(state).map_err(|source| RecordsError::Corrupt {
            path: self.path.clone(),
            source,
        })?;
        write_durably(&self.path, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::{LocationRecord, Records, RecordsError, RegistrationRecord, lock, owner};
    #[cfg(unix)]
    use super::{lock_runtime, runtime_directory_in};
    use crate::config::ProviderKind;
    use crate::github::{Repository, RepositoryId};
    use crate::provider::Location;
    use googletest::prelude::*;

    fn location(place: &str) -> LocationRecord {
        LocationRecord {
            provider: ProviderKind::Incus,
            location: Location::new(place.to_owned()),
        }
    }

    fn registration(name: &str) -> RegistrationRecord {
        RegistrationRecord {
            repository: Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            name: name.to_owned(),
            runner_id: None,
            requested_at: 1_000,
            label: None,
            public_consent: false,
        }
    }

    /// Every change is saved before the call returns, so a new load sees exactly the
    /// changes made so far.
    #[test]
    fn records_persist_across_loads() {
        let directory = tempfile::tempdir().unwrap();
        let records = Records::load(directory.path()).unwrap();
        assert_that!(records.locations(), is_empty());

        // A location is recorded once.
        for place in ["local:default", "local:default/fast", "local:default"] {
            records.add_location(&location(place)).unwrap();
        }
        records.add_registration(registration("first")).unwrap();
        records.add_registration(registration("second")).unwrap();
        records.set_runner_id("second", 42).unwrap();
        records.remove_registration("first").unwrap();

        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(
            reloaded.locations(),
            elements_are![
                eq(&location("local:default")),
                eq(&location("local:default/fast"))
            ]
        );
        let mut expected = registration("second");
        expected.runner_id = Some(42);
        assert_that!(reloaded.registrations(), elements_are![eq(&expected)]);
    }

    /// The records of gh-runner 0.1 have no locations, and their VMs can be removed.
    #[test]
    fn records_of_gh_runner_0_1_load() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("records.json"),
            r#"{"vms": [{"name": "gh-runner-a", "provider": "incus", "location": null}], "registrations": []}"#,
        )
        .unwrap();
        let records = Records::load(directory.path()).unwrap();
        assert_that!(records.locations(), is_empty());
        assert_that!(records.vms(), len(eq(1)));
        records.remove_vm("gh-runner-a").unwrap();
        assert_that!(Records::load(directory.path()).unwrap().vms(), is_empty());
    }

    /// The owner is created once and read back on every later start, and a file that does
    /// not hold one is an error rather than a new owner, which would disown the VMs.
    #[test]
    fn the_owner_persists() {
        let directory = tempfile::tempdir().unwrap();
        let first = owner(directory.path()).unwrap();
        assert_eq!(owner(directory.path()).unwrap(), first);

        std::fs::write(directory.path().join("owner"), "not an owner").unwrap();
        assert_that!(
            owner(directory.path()),
            err(matches_pattern!(RecordsError::InvalidOwner { .. }))
        );
    }

    #[test]
    fn corrupt_records_are_an_error() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("records.json"), "{").unwrap();
        assert_that!(
            Records::load(directory.path()),
            err(matches_pattern!(RecordsError::Corrupt { .. }))
        );
    }

    #[test]
    fn a_second_lock_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let held = lock(directory.path()).unwrap();
        assert_that!(
            lock(directory.path()),
            err(matches_pattern!(RecordsError::Locked { .. }))
        );
        drop(held);
        assert!(lock(directory.path()).is_ok());
    }

    /// A second `up` on the same data directory is refused even when it uses another runtime
    /// directory, as under `sudo` with the user's state directory, so the records keep one
    /// writer.
    #[cfg(unix)]
    #[test]
    fn the_data_directory_lock_holds_across_runtime_directories() {
        let data = tempfile::tempdir().unwrap();
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let held = [
            lock(data.path()).unwrap(),
            lock_runtime(first.path()).unwrap(),
        ];

        // The other runtime directory is free, the data directory is not.
        let runtime = lock_runtime(second.path()).unwrap();
        assert_that!(
            lock(data.path()),
            err(matches_pattern!(RecordsError::Locked { .. }))
        );
        // The same runtime directory is refused too.
        assert_that!(
            lock_runtime(first.path()),
            err(matches_pattern!(RecordsError::Locked { .. }))
        );
        drop((held, runtime));
    }

    /// The runtime directory is created owner-only, and an entry of that name is refused
    /// when it is a link, even to a fitting directory, or a directory others may enter.
    #[cfg(unix)]
    #[test]
    fn the_runtime_directory_is_this_users_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let temporary = tempfile::tempdir().unwrap();
        let path = runtime_directory_in(temporary.path()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A second call reuses it.
        assert_eq!(runtime_directory_in(temporary.path()).unwrap(), path);

        // A link planted in its place, to a directory that would otherwise pass
        let elsewhere = tempfile::tempdir().unwrap();
        let target = runtime_directory_in(elsewhere.path()).unwrap();
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_that!(
            runtime_directory_in(temporary.path()),
            err(matches_pattern!(
                RecordsError::UnsafeRuntimeDirectory { .. }
            ))
        );

        // A directory of the wrong mode
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_that!(
            runtime_directory_in(temporary.path()),
            err(matches_pattern!(
                RecordsError::UnsafeRuntimeDirectory { .. }
            ))
        );
    }
}
